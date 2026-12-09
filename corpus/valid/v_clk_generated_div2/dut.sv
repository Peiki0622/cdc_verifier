module v_clk_generated_div2 (
    input  logic clk_a,
    input  logic rst_n,
    input  logic d_in,
    output logic q_out
);
    logic clk_div2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) clk_div2 <= 1'b0;
        else        clk_div2 <= ~clk_div2;
    end

    logic src_q;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) src_q <= 1'b0;
        else        src_q <= d_in;
    end

    always_ff @(posedge clk_div2 or negedge rst_n) begin
        if (!rst_n) q_out <= 1'b0;
        else        q_out <= src_q;
    end
endmodule
