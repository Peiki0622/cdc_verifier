module v_rst_sync_single (
    input  logic clk_a,
    input  logic rst_n,
    input  logic aux_rst_n,
    input  logic d_in,
    input  logic clr_in,
    output logic q_out,
    output logic aux_q
);
    logic rst_sync1, rst_sync2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin
            rst_sync1 <= 1'b0;
            rst_sync2 <= 1'b0;
        end else begin
            rst_sync1 <= 1'b1;
            rst_sync2 <= rst_sync1;
        end
    end

    always_ff @(posedge clk_a or negedge aux_rst_n) begin
        if (!aux_rst_n) aux_q <= 1'b0;
        else            aux_q <= d_in;
    end

    logic pipe_q, clr_q;
    always_ff @(posedge clk_a or negedge rst_sync2) begin //@mut site=rst_pipe id=pipe rst=rst_sync2 alt_rst=aux_rst_n
        if (!rst_sync2) begin
            pipe_q <= 1'b0;
            clr_q  <= 1'b0;
        end else begin
            pipe_q <= d_in;
            clr_q  <= clr_in;
        end
    end

    //@mut-begin site=rst_consumer id=cons clk=clk_a sync_rst=rst_sync2 raw_rst=rst_n clr=clr_q q=q_out d=pipe_q
    always_ff @(posedge clk_a or negedge rst_sync2) begin
        if (!rst_sync2) q_out <= 1'b0;
        else            q_out <= pipe_q & ~clr_q;
    end
    //@mut-end
endmodule
