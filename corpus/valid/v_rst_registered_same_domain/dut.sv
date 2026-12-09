module v_rst_registered_same_domain (
    input  logic clk_a,
    input  logic rst_n,
    input  logic sw_rst_req,
    input  logic d_in,
    output logic q_out
);
    logic rs1, rs2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin rs1 <= 1'b0; rs2 <= 1'b0; end
        else        begin rs1 <= 1'b1; rs2 <= rs1;  end
    end

    logic local_rst_q;
    always_ff @(posedge clk_a or negedge rs2) begin
        if (!rs2) local_rst_q <= 1'b0;
        else      local_rst_q <= ~sw_rst_req;
    end

    always_ff @(posedge clk_a or negedge local_rst_q) begin
        if (!local_rst_q) q_out <= 1'b0;
        else              q_out <= d_in;
    end
endmodule
